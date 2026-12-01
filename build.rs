//! Build script for the `kryphocron-lexicons` companion crate.
//!
//! Pipeline shape :
//!
//! 1. Stage the non-procedure lexicons as codegen input.
//! 2. Produce `OUT_DIR/codegen-output/`. If `generated/` holds output
//!    exported from exactly this input (its `stamp.json` records the
//!    input digest), copy it and check it against the stamped output
//!    digest. Otherwise find `proto-blue-codegen` on `PATH` and run it
//!    as a subprocess (0.3.x ships only as a binary).
//!    `KRYPHOCRON_EXPORT_GENERATED=1` always runs codegen and writes
//!    `generated/`, for release.
//! 3. Parse `kryphocron-manifest.json` and `.kryphocron-manifest.lock`
//!    plus `version.json`.
//! 4. Three-way consistency check: the NSID sets from
//!    `lexicons/`, the manifest, and the codegen output must
//!    match. Mismatch in any direction is a build failure with a
//!    diagnostic message naming the offending NSID(s).
//! 5. Lockfile validation: `tier` immutable, `deprecated_in`
//!    monotonic, `successor` monotonic. New lexicons added to the
//!    lockfile inherit `first_seen_in_lexicon_set_version` from
//!    `version.json`. Stale committed lockfile fails with a
//!    regenerate-and-commit instruction.
//! 6. Private-tier structural validation: every private-tier
//!    lexicon must declare an `audienceList` field — a string with
//!    `at-uri` format referencing a `policy.audience` record —
//!    unless the manifest entry carries `audience_exempt: true`
//!    with an `exemption_reason`. Exemption is only valid for
//!    substrate-class capabilities or implicit-substrate-trust oracle
//!    consumers.
//! 7. Codegen hash: the SHA-256 digest of the codegen output, which
//!    the runtime crate exposes as a constant for comparing builds.
//!    Shipped output must match the digest in its stamp.
//! 8. Emit `OUT_DIR/codegen-entry.rs` (path-redirected entrypoint
//!    that mounts the codegen output at `crate::tools`) and
//!    `OUT_DIR/registry.rs` (the `KRYPHOCRON_LEXICON_REGISTRY`
//!    constant plus the `impl Tier { pub const fn from_nsid }`
//!    generated from the registry).
//!
//! Operators rebuilding kryphocron-lexicons after lexicon JSON,
//! manifest, or lockfile changes will see the relevant failure mode
//! surface as a compile-time error.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use proto_blue_lexicon::LexiconDoc;
use serde::Deserialize;
use sha2::Digest;

// ============================================================
// Top-level entrypoint.
// ============================================================

fn main() {
    if let Err(err) = run() {
        eprintln!("kryphocron-lexicons build failure:\n\n{err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), BuildError> {
    let manifest_dir = PathBuf::from(env_var("CARGO_MANIFEST_DIR")?);
    let out_dir = PathBuf::from(env_var("OUT_DIR")?);

    // Force re-run on any input file change.
    rerun_if_inputs_changed(&manifest_dir)?;

    // ---- Read inputs ----
    let lexicons_dir = manifest_dir.join("lexicons");
    let manifest_path = manifest_dir.join("kryphocron-manifest.json");
    let lock_path = manifest_dir.join(".kryphocron-manifest.lock");
    let version_path = manifest_dir.join("version.json");

    let manifest = read_manifest(&manifest_path)?;
    let lockfile = read_lockfile(&lock_path)?;
    let version_doc = read_version(&version_path)?;

    let lexicon_files = discover_lexicon_files(&lexicons_dir)?;
    let parsed_lexicons = parse_lexicons(&lexicon_files)?;

    // ---- Run codegen ----
    // Procedures are excluded: their codegen is an XRPC client that would
    // pull an HTTP stack into this crate. They ship as JSON only.
    let (codegen_in, codegen_input_nsids) =
        stage_codegen_inputs(&lexicons_dir, &lexicon_files, &out_dir)?;
    let codegen_out = out_dir.join("codegen-output");
    reset_dir(&codegen_out)?;
    let codegen_hash = produce_codegen(&manifest_dir, &codegen_in, &codegen_out)?;
    let codegen_nsids = discover_codegen_nsids(&codegen_out)?;

    // ---- Three-way consistency ----
    let lexicon_nsids: BTreeSet<String> =
        parsed_lexicons.keys().cloned().collect();
    let manifest_nsids: BTreeSet<String> =
        manifest.lexicons.keys().cloned().collect();

    three_way_consistency_check(
        &lexicon_nsids,
        &manifest_nsids,
        &codegen_input_nsids,
        &codegen_nsids,
    )?;

    // ---- Manifest kind vs lexicon main-def type ----
    validate_manifest_kinds(&manifest, &parsed_lexicons)?;

    // ---- Lockfile validation ----
    let updated_lockfile = validate_lockfile(&manifest, &lockfile, &version_doc)?;
    write_lockfile_freshness_artifact(&out_dir, &lock_path, &updated_lockfile)?;

    // ---- Private-tier structural validation ----
    validate_private_tier_audience_refs(&manifest, &parsed_lexicons)?;

    // ---- Emit generated artifacts ----
    write_codegen_entry(&out_dir, &codegen_out)?;
    write_registry(&out_dir, &manifest, &codegen_hash)?;
    write_lexicon_jsons(&out_dir, &lexicon_files)?;

    Ok(())
}

fn env_var(name: &str) -> Result<String, BuildError> {
    std::env::var(name).map_err(|_| BuildError::Env(name.to_string()))
}

fn rerun_if_inputs_changed(manifest_dir: &Path) -> Result<(), BuildError> {
    for rel in [
        "kryphocron-manifest.json",
        ".kryphocron-manifest.lock",
        "version.json",
        "build.rs",
    ] {
        println!("cargo:rerun-if-changed={}", manifest_dir.join(rel).display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("lexicons").display()
    );
    // Recursively register every lexicon file.
    visit_lexicon_files(&manifest_dir.join("lexicons"), &mut |p| {
        println!("cargo:rerun-if-changed={}", p.display());
        Ok(())
    })?;
    Ok(())
}

// ============================================================
// File discovery.
// ============================================================

fn discover_lexicon_files(dir: &Path) -> Result<Vec<PathBuf>, BuildError> {
    let mut out = Vec::new();
    visit_lexicon_files(dir, &mut |p| {
        out.push(p.to_path_buf());
        Ok(())
    })?;
    out.sort();
    Ok(out)
}

fn visit_lexicon_files<F>(dir: &Path, f: &mut F) -> Result<(), BuildError>
where
    F: FnMut(&Path) -> Result<(), BuildError>,
{
    if !dir.exists() {
        return Err(BuildError::Io(format!(
            "lexicons directory not found at {}",
            dir.display()
        )));
    }
    let entries = fs::read_dir(dir).map_err(|e| {
        BuildError::Io(format!("read_dir {}: {e}", dir.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| BuildError::Io(format!("read_dir entry: {e}")))?;
        let path = entry.path();
        if path.is_dir() {
            visit_lexicon_files(&path, f)?;
        } else if path.extension().is_some_and(|e| e == "json") {
            f(&path)?;
        }
    }
    Ok(())
}

// ============================================================
// Manifest / lockfile / version document.
// ============================================================

#[derive(Debug, Deserialize)]
struct Manifest {
    manifest_version: String,
    lexicons: BTreeMap<String, ManifestEntry>,
}

/// What a manifest entry describes. Records carry a tier and populate
/// the registry and lockfile; procedures carry no tier and are shipped
/// as lexicon JSON only, with no codegen.
#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum LexiconKind {
    #[default]
    Record,
    Procedure,
}

impl LexiconKind {
    fn as_str(self) -> &'static str {
        match self {
            LexiconKind::Record => "record",
            LexiconKind::Procedure => "procedure",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    #[serde(default)]
    kind: LexiconKind,
    // Required for records, forbidden for procedures; enforced by
    // `validate_manifest_kinds`.
    #[serde(default)]
    tier: Option<String>,
    // Every entry carries a per-lexicon version. It is
    // deserialized so a missing one fails the build, but the
    // value is not consumed yet.
    #[allow(dead_code)]
    lexicon_version: String,
    #[serde(default)]
    deprecated_in: Option<String>,
    #[serde(default)]
    successor: Option<String>,
    #[serde(default)]
    audience_exempt: bool,
    #[serde(default)]
    exemption_reason: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct Lockfile {
    #[allow(dead_code)]
    lock_version: String,
    lexicons: BTreeMap<String, LockEntry>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LockEntry {
    tier_locked: String,
    deprecated_in_locked: Option<String>,
    successor_locked: Option<String>,
    first_seen_in_lexicon_set_version: String,
}

#[derive(Debug, Deserialize)]
struct VersionDoc {
    version: String,
    #[allow(dead_code)]
    #[serde(default)]
    compatibility: serde_json::Value,
}

fn read_manifest(p: &Path) -> Result<Manifest, BuildError> {
    let raw = fs::read_to_string(p)
        .map_err(|e| BuildError::Io(format!("read {}: {e}", p.display())))?;
    let m: Manifest = serde_json::from_str(&raw)
        .map_err(|e| BuildError::ManifestParse(format!("{e}")))?;
    if m.manifest_version != "1.0.0" {
        return Err(BuildError::ManifestSchemaVersion(m.manifest_version));
    }
    Ok(m)
}

fn read_lockfile(p: &Path) -> Result<Option<Lockfile>, BuildError> {
    if !p.exists() {
        // No lockfile means a first build: return None and the
        // lockfile is created downstream.
        return Ok(None);
    }
    let raw = fs::read_to_string(p)
        .map_err(|e| BuildError::Io(format!("read {}: {e}", p.display())))?;
    let lf: Lockfile = serde_json::from_str(&raw)
        .map_err(|e| BuildError::LockfileParse(format!("{e}")))?;
    if lf.lock_version != "1.0.0" {
        return Err(BuildError::LockfileSchemaVersion(lf.lock_version));
    }
    Ok(Some(lf))
}

fn read_version(p: &Path) -> Result<VersionDoc, BuildError> {
    let raw = fs::read_to_string(p)
        .map_err(|e| BuildError::Io(format!("read {}: {e}", p.display())))?;
    serde_json::from_str(&raw).map_err(|e| BuildError::VersionParse(format!("{e}")))
}

// ============================================================
// Lexicon parsing (for private-tier structural validation).
// ============================================================

fn parse_lexicons(paths: &[PathBuf]) -> Result<BTreeMap<String, LexiconDoc>, BuildError> {
    let mut out = BTreeMap::new();
    for path in paths {
        let raw = fs::read_to_string(path)
            .map_err(|e| BuildError::Io(format!("read {}: {e}", path.display())))?;
        let doc: LexiconDoc = serde_json::from_str(&raw)
            .map_err(|e| BuildError::LexiconParse {
                path: path.display().to_string(),
                detail: format!("{e}"),
            })?;
        let nsid = doc.id.clone();
        if out.insert(nsid.clone(), doc).is_some() {
            return Err(BuildError::DuplicateLexicon(nsid));
        }
    }
    Ok(out)
}

// ============================================================
// Codegen subprocess invocation (fallback path).
// ============================================================

/// Remove and recreate `dir`, so output from an earlier build (for
/// example, a lexicon since removed) cannot leak into this one.
fn reset_dir(dir: &Path) -> Result<(), BuildError> {
    if dir.exists() {
        fs::remove_dir_all(dir)
            .map_err(|e| BuildError::Io(format!("remove {}: {e}", dir.display())))?;
    }
    fs::create_dir_all(dir)
        .map_err(|e| BuildError::Io(format!("create {}: {e}", dir.display())))
}

/// Copy every non-procedure lexicon into `OUT_DIR/codegen-input/`,
/// keeping its path relative to `lexicons/`, and return that directory
/// with the NSIDs staged.
fn stage_codegen_inputs(
    lexicons_dir: &Path,
    lexicon_files: &[PathBuf],
    out_dir: &Path,
) -> Result<(PathBuf, BTreeSet<String>), BuildError> {
    use proto_blue_lexicon::types::LexUserType;

    let staging = out_dir.join("codegen-input");
    reset_dir(&staging)?;
    let mut nsids = BTreeSet::new();
    for path in lexicon_files {
        let raw = fs::read_to_string(path)
            .map_err(|e| BuildError::Io(format!("read {}: {e}", path.display())))?;
        let doc: LexiconDoc = serde_json::from_str(&raw).map_err(|e| BuildError::LexiconParse {
            path: path.display().to_string(),
            detail: format!("{e}"),
        })?;
        if matches!(doc.defs.get("main"), Some(LexUserType::Procedure(_))) {
            continue;
        }
        let rel = path.strip_prefix(lexicons_dir).map_err(|e| {
            BuildError::Io(format!("{} outside lexicons/: {e}", path.display()))
        })?;
        let dest = staging.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| BuildError::Io(format!("create {}: {e}", parent.display())))?;
        }
        fs::write(&dest, raw)
            .map_err(|e| BuildError::Io(format!("write {}: {e}", dest.display())))?;
        nsids.insert(doc.id);
    }
    Ok((staging, nsids))
}

fn run_codegen(lexicons_dir: &Path, out_dir: &Path) -> Result<(), BuildError> {
    let codegen_binary = which::which("proto-blue-codegen").map_err(|_| {
        BuildError::CodegenBinaryMissing
    })?;

    let status = Command::new(&codegen_binary)
        .arg("--lexicons")
        .arg(lexicons_dir)
        .arg("--output")
        .arg(out_dir)
        .status()
        .map_err(|e| BuildError::CodegenSpawn(format!("{e}")))?;

    if !status.success() {
        return Err(BuildError::CodegenFailed(
            status.code().unwrap_or(-1),
        ));
    }
    Ok(())
}

// ============================================================
// Shipped codegen output.
// ============================================================

/// Directory, relative to the crate root, holding the codegen output
/// that ships in the published crate. Not tracked in git; written by
/// a release build with `EXPORT_ENV` set.
const SHIPPED_DIR: &str = "generated";

/// Set to `1` to run codegen and write its output and stamp to
/// `SHIPPED_DIR`. Used at release time.
const EXPORT_ENV: &str = "KRYPHOCRON_EXPORT_GENERATED";

/// Set to `1` to fail rather than run codegen when the shipped output
/// is missing or stale. Used to prove a package builds without the
/// codegen binary.
const REQUIRE_SHIPPED_ENV: &str = "KRYPHOCRON_REQUIRE_SHIPPED";

/// `SHIPPED_DIR/stamp.json`: digests of the codegen input the shipped
/// output was generated from, and of the output itself.
#[derive(Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    inputs_sha256: String,
    output_sha256: String,
}

/// Fill `codegen_out` and return the digest of its contents.
///
/// - With `EXPORT_ENV` set, run codegen and also write the output and
///   a stamp to `SHIPPED_DIR`.
/// - Otherwise, if `SHIPPED_DIR` holds output generated from exactly
///   the current codegen input, use it. Its files must hash to the
///   stamped digest, so an edit to the shipped code fails the build.
/// - Otherwise, run codegen, which needs the binary on `PATH`.
fn produce_codegen(
    manifest_dir: &Path,
    codegen_in: &Path,
    codegen_out: &Path,
) -> Result<String, BuildError> {
    println!("cargo:rerun-if-env-changed={EXPORT_ENV}");
    println!("cargo:rerun-if-env-changed={REQUIRE_SHIPPED_ENV}");
    let shipped = manifest_dir.join(SHIPPED_DIR);
    let shipped_out = shipped.join("codegen-output");
    let stamp_path = shipped.join("stamp.json");
    println!("cargo:rerun-if-changed={}", stamp_path.display());

    let inputs_sha256 = hash_tree(codegen_in, "json")?;

    if env_flag(EXPORT_ENV) {
        run_codegen(codegen_in, codegen_out)?;
        let output_sha256 = hash_tree(codegen_out, "rs")?;
        reset_dir(&shipped)?;
        copy_tree(codegen_out, &shipped_out)?;
        let stamp = Stamp {
            inputs_sha256,
            output_sha256: output_sha256.clone(),
        };
        let text = serde_json::to_string_pretty(&stamp)
            .map_err(|e| BuildError::Io(format!("serialize stamp: {e}")))?;
        fs::write(&stamp_path, format!("{text}\n"))
            .map_err(|e| BuildError::Io(format!("write {}: {e}", stamp_path.display())))?;
        return Ok(output_sha256);
    }

    let stamp = read_stamp(&stamp_path)?;
    match stamp {
        Some(stamp) if stamp.inputs_sha256 == inputs_sha256 => {
            for (_, path) in collect_files(&shipped_out, "rs")? {
                println!("cargo:rerun-if-changed={}", path.display());
            }
            copy_tree(&shipped_out, codegen_out)?;
            let output_sha256 = hash_tree(codegen_out, "rs")?;
            if output_sha256 != stamp.output_sha256 {
                return Err(BuildError::ShippedCodegenModified {
                    expected: stamp.output_sha256,
                    actual: output_sha256,
                });
            }
            Ok(output_sha256)
        }
        stamp => {
            if env_flag(REQUIRE_SHIPPED_ENV) {
                return Err(BuildError::ShippedCodegenUnusable {
                    stale: stamp.is_some(),
                });
            }
            run_codegen(codegen_in, codegen_out)?;
            hash_tree(codegen_out, "rs")
        }
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1")
}

fn read_stamp(p: &Path) -> Result<Option<Stamp>, BuildError> {
    if !p.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(p)
        .map_err(|e| BuildError::Io(format!("read {}: {e}", p.display())))?;
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|e| BuildError::Io(format!("parse {}: {e}", p.display())))
}

/// Every file under `dir` with extension `ext`, as (relative path with
/// `/` separators, full path), sorted by relative path. The separator
/// is fixed so digests agree across platforms.
fn collect_files(dir: &Path, ext: &str) -> Result<Vec<(String, PathBuf)>, BuildError> {
    fn inner(
        root: &Path,
        dir: &Path,
        ext: &str,
        out: &mut Vec<(String, PathBuf)>,
    ) -> Result<(), BuildError> {
        let entries = fs::read_dir(dir)
            .map_err(|e| BuildError::Io(format!("read_dir {}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| BuildError::Io(format!("read_dir entry: {e}")))?;
            let path = entry.path();
            if path.is_dir() {
                inner(root, &path, ext, out)?;
            } else if path.extension().is_some_and(|e| e == ext) {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| BuildError::Io(format!("{}: {e}", path.display())))?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, path));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    inner(dir, dir, ext, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), BuildError> {
    for (rel, path) in collect_files(src, "rs")? {
        let dest = dst.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| BuildError::Io(format!("create {}: {e}", parent.display())))?;
        }
        fs::copy(&path, &dest).map_err(|e| {
            BuildError::Io(format!("copy {} to {}: {e}", path.display(), dest.display()))
        })?;
    }
    Ok(())
}

fn discover_codegen_nsids(codegen_out: &Path) -> Result<BTreeSet<String>, BuildError> {
    let mut out = BTreeSet::new();
    visit_codegen_files(codegen_out, &mut |p, relpath| {
        // Files at <out>/tools/kryphocron/.../<lexicon>.rs map back
        // to NSID `tools.kryphocron.....<lexicon>`. Skip the
        // synthesized mod.rs files.
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if fname == "mod.rs" {
            return Ok(());
        }
        // relpath looks like `tools/kryphocron/feed/postPrivate.rs`
        let nsid_path = relpath
            .trim_end_matches(".rs")
            .replace(std::path::MAIN_SEPARATOR, ".");
        if nsid_path.starts_with("tools.kryphocron.") {
            out.insert(nsid_path);
        }
        Ok(())
    })?;
    Ok(out)
}

fn visit_codegen_files<F>(dir: &Path, f: &mut F) -> Result<(), BuildError>
where
    F: FnMut(&Path, &str) -> Result<(), BuildError>,
{
    fn inner<F>(root: &Path, dir: &Path, f: &mut F) -> Result<(), BuildError>
    where
        F: FnMut(&Path, &str) -> Result<(), BuildError>,
    {
        let entries = fs::read_dir(dir).map_err(|e| {
            BuildError::Io(format!("read_dir {}: {e}", dir.display()))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| BuildError::Io(format!("read_dir entry: {e}")))?;
            let path = entry.path();
            if path.is_dir() {
                inner(root, &path, f)?;
            } else if path.extension().is_some_and(|e| e == "rs") {
                let rel = path.strip_prefix(root).unwrap();
                let rel_str = rel.to_string_lossy().to_string();
                f(&path, &rel_str)?;
            }
        }
        Ok(())
    }
    inner(dir, dir, f)
}

// ============================================================
// Three-way consistency.
// ============================================================

/// `codegen_expected` is the subset of `lexicon` handed to codegen
/// (everything but procedures); the codegen output must match it.
fn three_way_consistency_check(
    lexicon: &BTreeSet<String>,
    manifest: &BTreeSet<String>,
    codegen_expected: &BTreeSet<String>,
    codegen: &BTreeSet<String>,
) -> Result<(), BuildError> {
    let lexicon_minus_manifest: Vec<String> =
        lexicon.difference(manifest).cloned().collect();
    let manifest_minus_lexicon: Vec<String> =
        manifest.difference(lexicon).cloned().collect();
    let lexicon_minus_codegen: Vec<String> =
        codegen_expected.difference(codegen).cloned().collect();
    let codegen_minus_lexicon: Vec<String> =
        codegen.difference(codegen_expected).cloned().collect();

    if lexicon_minus_manifest.is_empty()
        && manifest_minus_lexicon.is_empty()
        && lexicon_minus_codegen.is_empty()
        && codegen_minus_lexicon.is_empty()
    {
        return Ok(());
    }

    Err(BuildError::NsidSetMismatch {
        lexicon_minus_manifest,
        manifest_minus_lexicon,
        lexicon_minus_codegen,
        codegen_minus_lexicon,
    })
}

// ============================================================
// Manifest kind validation.
// ============================================================

/// Every manifest entry's `kind` must match its lexicon's `main` def
/// type. Records must carry a tier; procedures must carry no tier and
/// no audience exemption, since both are record-tier concepts.
fn validate_manifest_kinds(
    manifest: &Manifest,
    parsed_lexicons: &BTreeMap<String, LexiconDoc>,
) -> Result<(), BuildError> {
    use proto_blue_lexicon::types::LexUserType;

    for (nsid, entry) in &manifest.lexicons {
        let doc = parsed_lexicons.get(nsid).ok_or_else(|| {
            BuildError::ManifestParse(format!("manifest NSID `{nsid}` has no lexicon JSON"))
        })?;
        let main_type = doc.defs.get("main").map_or("none", LexUserType::type_name);
        let main_matches = matches!(
            (entry.kind, doc.defs.get("main")),
            (LexiconKind::Record, Some(LexUserType::Record(_)))
                | (LexiconKind::Procedure, Some(LexUserType::Procedure(_)))
        );
        if !main_matches {
            return Err(BuildError::KindMismatch {
                nsid: nsid.clone(),
                kind: entry.kind.as_str(),
                main_type: main_type.to_string(),
            });
        }
        match entry.kind {
            LexiconKind::Record if entry.tier.is_none() => {
                return Err(BuildError::RecordMissingTier(nsid.clone()));
            }
            LexiconKind::Procedure
                if entry.tier.is_some()
                    || entry.audience_exempt
                    || entry.exemption_reason.is_some() =>
            {
                return Err(BuildError::ProcedureCarriesTierFields(nsid.clone()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Record entries with their tier. Only valid after
/// `validate_manifest_kinds` has run.
fn record_entries(manifest: &Manifest) -> impl Iterator<Item = (&String, &ManifestEntry, &str)> {
    manifest.lexicons.iter().filter_map(|(nsid, entry)| match entry.kind {
        LexiconKind::Record => entry.tier.as_deref().map(|tier| (nsid, entry, tier)),
        LexiconKind::Procedure => None,
    })
}

// ============================================================
// Lockfile validation.
// ============================================================

fn validate_lockfile(
    manifest: &Manifest,
    lockfile: &Option<Lockfile>,
    version: &VersionDoc,
) -> Result<Lockfile, BuildError> {
    let prior = lockfile.clone().unwrap_or_else(|| Lockfile {
        lock_version: "1.0.0".to_string(),
        lexicons: BTreeMap::new(),
    });

    let mut updated = Lockfile {
        lock_version: "1.0.0".to_string(),
        lexicons: BTreeMap::new(),
    };

    for (nsid, entry, tier) in record_entries(manifest) {
        let new_lock = LockEntry {
            tier_locked: tier.to_string(),
            deprecated_in_locked: entry.deprecated_in.clone(),
            successor_locked: entry.successor.clone(),
            first_seen_in_lexicon_set_version: prior
                .lexicons
                .get(nsid)
                .map_or_else(
                    || version.version.clone(),
                    |e| e.first_seen_in_lexicon_set_version.clone(),
                ),
        };

        if let Some(prior_entry) = prior.lexicons.get(nsid) {
            // tier is immutable.
            if prior_entry.tier_locked != new_lock.tier_locked {
                return Err(BuildError::TierImmutableViolated {
                    nsid: nsid.clone(),
                    locked: prior_entry.tier_locked.clone(),
                    current: new_lock.tier_locked.clone(),
                });
            }
            // deprecated_in is monotonic — once set, cannot
            // be cleared or changed.
            if prior_entry.deprecated_in_locked.is_some()
                && prior_entry.deprecated_in_locked != new_lock.deprecated_in_locked
            {
                return Err(BuildError::DeprecationMonotonicityViolated {
                    nsid: nsid.clone(),
                    locked: prior_entry.deprecated_in_locked.clone(),
                    current: new_lock.deprecated_in_locked.clone(),
                });
            }
            // successor is monotonic — once set, cannot change.
            if prior_entry.successor_locked.is_some()
                && prior_entry.successor_locked != new_lock.successor_locked
            {
                return Err(BuildError::SuccessorMonotonicityViolated {
                    nsid: nsid.clone(),
                    locked: prior_entry.successor_locked.clone(),
                    current: new_lock.successor_locked.clone(),
                });
            }
        }

        updated.lexicons.insert(nsid.clone(), new_lock);
    }

    Ok(updated)
}

fn write_lockfile_freshness_artifact(
    out_dir: &Path,
    committed_lock_path: &Path,
    regenerated: &Lockfile,
) -> Result<(), BuildError> {
    let regenerated_text = serde_json::to_string_pretty(&LockfileSerialize::from(regenerated))
        .map_err(|e| BuildError::Io(format!("serialize regenerated lockfile: {e}")))?;
    let regenerated_text = format!("{regenerated_text}\n");

    // Write to OUT_DIR so operators can inspect during a stale-lock
    // failure: `cp $OUT_DIR/.kryphocron-manifest.lock.regenerated
    // .kryphocron-manifest.lock`.
    let staging = out_dir.join(".kryphocron-manifest.lock.regenerated");
    fs::write(&staging, &regenerated_text)
        .map_err(|e| BuildError::Io(format!("write {}: {e}", staging.display())))?;

    if committed_lock_path.exists() {
        let committed = fs::read_to_string(committed_lock_path).map_err(|e| {
            BuildError::Io(format!("read {}: {e}", committed_lock_path.display()))
        })?;
        if normalize_json_text(&committed) != normalize_json_text(&regenerated_text) {
            return Err(BuildError::StaleLockfile {
                staging: staging.display().to_string(),
                committed: committed_lock_path.display().to_string(),
            });
        }
    }

    Ok(())
}

/// Sort and re-serialize JSON to ignore whitespace and key-order
/// differences when comparing committed vs regenerated lockfile.
fn normalize_json_text(s: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
        return s.to_string();
    };
    let canonical = canonicalize_json(v);
    serde_json::to_string(&canonical).unwrap_or_default()
}

/// Recursively rebuild a [`serde_json::Value`] with object keys in
/// sorted order. With `serde_json/preserve_order` enabled the
/// `Map` type is `IndexMap`, which preserves insertion order; the
/// comparison the lockfile-freshness check wants is structural, so
/// we explicitly canonicalize.
fn canonicalize_json(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => {
            let sorted: BTreeMap<String, serde_json::Value> = m
                .into_iter()
                .map(|(k, v)| (k, canonicalize_json(v)))
                .collect();
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(a) => {
            serde_json::Value::Array(a.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}

// Local serialize wrapper that mirrors LockEntry's field order
// without requiring a Serialize derive on the deserialize-side
// types. (Avoids exposing serde::Serialize publicly.)
#[derive(serde::Serialize)]
struct LockfileSerialize<'a> {
    lock_version: &'a str,
    lexicons: BTreeMap<&'a str, LockEntrySerialize<'a>>,
}

#[derive(serde::Serialize)]
struct LockEntrySerialize<'a> {
    tier_locked: &'a str,
    deprecated_in_locked: Option<&'a str>,
    successor_locked: Option<&'a str>,
    first_seen_in_lexicon_set_version: &'a str,
}

impl<'a> From<&'a Lockfile> for LockfileSerialize<'a> {
    fn from(lf: &'a Lockfile) -> Self {
        LockfileSerialize {
            lock_version: &lf.lock_version,
            lexicons: lf
                .lexicons
                .iter()
                .map(|(k, v)| (k.as_str(), LockEntrySerialize::from(v)))
                .collect(),
        }
    }
}

impl<'a> From<&'a LockEntry> for LockEntrySerialize<'a> {
    fn from(e: &'a LockEntry) -> Self {
        LockEntrySerialize {
            tier_locked: &e.tier_locked,
            deprecated_in_locked: e.deprecated_in_locked.as_deref(),
            successor_locked: e.successor_locked.as_deref(),
            first_seen_in_lexicon_set_version: &e.first_seen_in_lexicon_set_version,
        }
    }
}

// ============================================================
// Private-tier structural validation.
// ============================================================

fn validate_private_tier_audience_refs(
    manifest: &Manifest,
    parsed_lexicons: &BTreeMap<String, LexiconDoc>,
) -> Result<(), BuildError> {
    const AUDIENCE_REF: &str = "tools.kryphocron.policy.audience";

    for (nsid, entry, tier) in record_entries(manifest) {
        if tier != "private" {
            continue;
        }

        if entry.audience_exempt {
            // exemption requires a documented reason.
            if entry.exemption_reason.as_deref().unwrap_or("").is_empty() {
                return Err(BuildError::MissingExemptionReason(nsid.clone()));
            }
            continue;
        }

        // policy.audience itself is the audience mechanism; can't
        // be enforced to reference itself. Surface this as a
        // misconfiguration explicitly (operator must add
        // audience_exempt: true with reason).
        if nsid == AUDIENCE_REF {
            return Err(BuildError::AudienceMechanismMustBeExempt {
                nsid: nsid.clone(),
            });
        }

        let doc = parsed_lexicons.get(nsid).ok_or_else(|| {
            BuildError::ManifestParse(format!("private-tier NSID `{nsid}` has no lexicon JSON"))
        })?;

        if !lexicon_declares_audience_ref(doc) {
            return Err(BuildError::PrivateLexiconMissingAudienceRef {
                nsid: nsid.clone(),
                expected_ref: AUDIENCE_REF.to_string(),
            });
        }
    }

    Ok(())
}

fn lexicon_declares_audience_ref(doc: &LexiconDoc) -> bool {
    use proto_blue_lexicon::types::{LexObject, LexUserType};

    let Some(main) = doc.defs.get("main") else {
        return false;
    };

    let object: &LexObject = match main {
        LexUserType::Record(r) => &r.record,
        LexUserType::Object(o) => o,
        _ => return false,
    };

    // Private-tier lexicons must declare an `audienceList` field that is an
    // AT-URI reference to a tools.kryphocron.policy.audience record. The
    // reference is a live read-time pointer (not an embedded snapshot),
    // encoded at the lexicon level as a string with at-uri format. The rule
    // checks the field's presence and reference target, not its exact type
    // identity, so we match the conventional field name carrying the at-uri
    // format rather than a record-def ref. The field name
    // is matched explicitly because other at-uri-string fields (e.g.
    // publicCompanion) are not audience references.
    matches!(
        object.properties.get("audienceList"),
        Some(LexUserType::String(s)) if s.format.as_deref() == Some("at-uri")
    )
}

// ============================================================
// Tree digests (codegen hash, shipped-output stamp).
// ============================================================

/// SHA-256 over each `ext` file's relative path and contents, in path
/// order. Paths use `/`, so the digest is the same on every platform.
fn hash_tree(dir: &Path, ext: &str) -> Result<String, BuildError> {
    let mut hasher = sha2::Sha256::new();
    for (rel, path) in collect_files(dir, ext)? {
        let mut buf = Vec::new();
        fs::File::open(&path)
            .and_then(|mut f| f.read_to_end(&mut buf))
            .map_err(|e| BuildError::Io(format!("read {}: {e}", path.display())))?;
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(&buf);
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    Ok(hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

// ============================================================
// Code emission.
// ============================================================

fn write_codegen_entry(out_dir: &Path, codegen_out: &Path) -> Result<(), BuildError> {
    // The path-redirected entrypoint mounts codegen output at
    // `crate::tools::*` so generated `crate::tools::kryphocron::...`
    // references resolve correctly.
    let tools_mod = codegen_out.join("tools").join("mod.rs");
    let mut s = String::new();
    s.push_str("// Generated by kryphocron-lexicons/build.rs. Do not edit.\n\n");
    s.push_str("/// Codegen output — proto-blue-codegen module tree, mounted at `crate::tools`.\n");
    // The generated code does not carry rustdoc comments; suppress
    // the crate-level `missing_docs` lint for this subtree. Same
    // for clippy lints that fire on generated code shapes.
    s.push_str("#[allow(missing_docs)]\n");
    s.push_str("#[allow(clippy::all)]\n");
    s.push_str(&format!(
        "#[path = {:?}]\npub mod tools;\n",
        tools_mod.display().to_string()
    ));

    let dest = out_dir.join("codegen-entry.rs");
    fs::write(&dest, s).map_err(|e| BuildError::Io(format!("write {}: {e}", dest.display())))?;
    Ok(())
}

fn write_registry(
    out_dir: &Path,
    manifest: &Manifest,
    codegen_hash: &str,
) -> Result<(), BuildError> {
    let mut s = String::new();
    s.push_str("// Generated by kryphocron-lexicons/build.rs. Do not edit.\n\n");

    // ---- KRYPHOCRON_CODEGEN_HASH constant ----
    s.push_str("/// SHA-256 digest of the concatenated proto-blue-codegen output.\n");
    s.push_str("///\n");
    s.push_str("/// Published so two builds can be compared. The generated code is\n");
    s.push_str("/// rebuilt from the lexicons on every build, so a hand edit cannot\n");
    s.push_str("/// survive a rebuild; to extend generated types, add trait impls in\n");
    s.push_str("/// separate modules instead.\n");
    s.push_str(&format!(
        "pub const KRYPHOCRON_CODEGEN_HASH: &str = {codegen_hash:?};\n\n"
    ));

    // ---- KRYPHOCRON_LEXICON_REGISTRY constant ----
    s.push_str("/// Authoritative registry of v1 lexicons.\n");
    s.push_str("///\n");
    s.push_str("/// Generated from `kryphocron-manifest.json` at build time. The\n");
    s.push_str("/// substrate's runtime trust anchor is this compiled-in constant\n");
    s.push_str("/// (build-time-authoritative discipline); the on-disk\n");
    s.push_str("/// manifest is consulted at build time only.\n");
    s.push_str(
        "pub const KRYPHOCRON_LEXICON_REGISTRY: &[crate::LexiconRegistryEntry] = &[\n",
    );

    // Procedures carry no tier and are not part of the registry.
    let mut entries: Vec<(&String, &ManifestEntry, &str)> = record_entries(manifest).collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    for (nsid, entry, tier) in &entries {
        let tier_path = match *tier {
            "public" => "crate::Tier::Public",
            "private" => "crate::Tier::Private",
            other => {
                // Build script already rejected unknown tiers via
                // the lockfile validation path; defense in depth.
                return Err(BuildError::UnknownTier(other.to_string()));
            }
        };
        let deprecation = match (&entry.deprecated_in, &entry.successor) {
            (None, _) => "crate::DeprecationState::Active".to_string(),
            (Some(ver), succ) => {
                let semver = parse_semver(ver).ok_or_else(|| {
                    BuildError::ManifestParse(format!(
                        "deprecated_in `{ver}` on `{nsid}` is not a valid semver"
                    ))
                })?;
                let succ_lit = succ
                    .as_deref()
                    .map_or("None".to_string(), |s| format!("Some({s:?})"));
                format!(
                    "crate::DeprecationState::Deprecated {{ since_version: \
                     crate::SemVer::new({}, {}, {}), successor: {} }}",
                    semver.0, semver.1, semver.2, succ_lit
                )
            }
        };

        s.push_str(&format!(
            "    crate::LexiconRegistryEntry {{ nsid: {nsid:?}, tier: {tier_path}, deprecation: {deprecation} }},\n"
        ));
    }
    s.push_str("];\n\n");

    // ---- impl Tier { pub const fn from_nsid } ----
    s.push_str("impl crate::Tier {\n");
    s.push_str("    /// Map an NSID to its tier classification via the closed-\n");
    s.push_str("    /// namespace registry. `const fn`: the match is\n");
    s.push_str("    /// generated from the registry at build time.\n");
    s.push_str("    ///\n");
    s.push_str("    /// # Errors\n");
    s.push_str("    ///\n");
    s.push_str("    /// Returns [`crate::UnknownNsid::NotRegistered`] for any NSID\n");
    s.push_str("    /// not present in `KRYPHOCRON_LEXICON_REGISTRY`.\n");
    s.push_str(
        "    pub fn from_nsid(nsid: &proto_blue_syntax::Nsid) -> Result<crate::Tier, crate::UnknownNsid> {\n",
    );
    s.push_str("        match nsid.as_str() {\n");
    for (nsid, _, tier) in &entries {
        let tier_path = match *tier {
            "public" => "crate::Tier::Public",
            "private" => "crate::Tier::Private",
            _ => unreachable!(),
        };
        s.push_str(&format!("            {nsid:?} => Ok({tier_path}),\n"));
    }
    s.push_str(
        "            _ => Err(crate::UnknownNsid::NotRegistered(nsid.clone())),\n",
    );
    s.push_str("        }\n");
    s.push_str("    }\n");
    s.push_str("}\n");

    let dest = out_dir.join("registry.rs");
    fs::write(&dest, s)
        .map_err(|e| BuildError::Io(format!("write {}: {e}", dest.display())))?;
    Ok(())
}

// ============================================================
// Raw lexicon JSON emission (runtime `lexicons()` accessor).
// ============================================================

// Lightweight projection used only to recover an NSID from a
// lexicon JSON's `id` field. `parse_lexicons` already proved every
// file deserializes into a full `LexiconDoc`; here we only need the
// NSID to label the (nsid, raw-json) pair, so a minimal struct keeps
// the second pass cheap and order-independent of the full parse.
#[derive(Deserialize)]
struct LexiconIdOnly {
    id: String,
}

// Emit `lexicon_jsons.rs` into OUT_DIR: a `&[(&str, &str)]` static
// pairing each lexicon's NSID with the verbatim JSON text shipped
// under `lexicons/`. lib.rs includes it and feeds each entry to
// `Lexicons::add_from_json` in the runtime accessor. Entries are
// sorted by NSID so the generated file is deterministic across
// builds. Both fields are written via `{:?}` so arbitrary JSON
// content (quotes, backslashes, newlines) is escaped into a valid
// Rust string literal without raw-string-delimiter collisions.
fn write_lexicon_jsons(out_dir: &Path, lexicon_files: &[PathBuf]) -> Result<(), BuildError> {
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(lexicon_files.len());
    for path in lexicon_files {
        let raw = fs::read_to_string(path)
            .map_err(|e| BuildError::Io(format!("read {}: {e}", path.display())))?;
        let id = serde_json::from_str::<LexiconIdOnly>(&raw)
            .map_err(|e| BuildError::LexiconParse {
                path: path.display().to_string(),
                detail: format!("recover id: {e}"),
            })?
            .id;
        pairs.push((id, raw));
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut s = String::new();
    s.push_str("// Generated by kryphocron-lexicons/build.rs. Do not edit.\n\n");
    s.push_str("/// Verbatim `tools.kryphocron.*` lexicon JSON shipped under\n");
    s.push_str("/// `lexicons/`, paired with each doc's NSID. Consumed by the\n");
    s.push_str("/// runtime [`crate::lexicons`] accessor.\n");
    s.push_str("pub(crate) static LEXICON_JSONS: &[(&str, &str)] = &[\n");
    for (nsid, raw) in &pairs {
        s.push_str(&format!("    ({nsid:?}, {raw:?}),\n"));
    }
    s.push_str("];\n");

    let dest = out_dir.join("lexicon_jsons.rs");
    fs::write(&dest, s).map_err(|e| BuildError::Io(format!("write {}: {e}", dest.display())))?;
    Ok(())
}

fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

// ============================================================
// Errors. (Build-script-internal; not part of the crate's public
// surface.)
// ============================================================

#[derive(Debug)]
enum BuildError {
    Env(String),
    Io(String),
    CodegenBinaryMissing,
    ShippedCodegenModified {
        expected: String,
        actual: String,
    },
    ShippedCodegenUnusable {
        stale: bool,
    },
    CodegenSpawn(String),
    CodegenFailed(i32),
    ManifestParse(String),
    ManifestSchemaVersion(String),
    LockfileParse(String),
    LockfileSchemaVersion(String),
    VersionParse(String),
    LexiconParse {
        path: String,
        detail: String,
    },
    DuplicateLexicon(String),
    NsidSetMismatch {
        lexicon_minus_manifest: Vec<String>,
        manifest_minus_lexicon: Vec<String>,
        lexicon_minus_codegen: Vec<String>,
        codegen_minus_lexicon: Vec<String>,
    },
    TierImmutableViolated {
        nsid: String,
        locked: String,
        current: String,
    },
    DeprecationMonotonicityViolated {
        nsid: String,
        locked: Option<String>,
        current: Option<String>,
    },
    SuccessorMonotonicityViolated {
        nsid: String,
        locked: Option<String>,
        current: Option<String>,
    },
    StaleLockfile {
        staging: String,
        committed: String,
    },
    PrivateLexiconMissingAudienceRef {
        nsid: String,
        expected_ref: String,
    },
    MissingExemptionReason(String),
    AudienceMechanismMustBeExempt {
        nsid: String,
    },
    UnknownTier(String),
    KindMismatch {
        nsid: String,
        kind: &'static str,
        main_type: String,
    },
    RecordMissingTier(String),
    ProcedureCarriesTierFields(String),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Env(v) => write!(f, "missing environment variable `{v}`"),
            BuildError::Io(d) => write!(f, "io: {d}"),
            BuildError::CodegenBinaryMissing => write!(
                f,
                "proto-blue-codegen binary not found on PATH.\n\
                 \n\
                 The published crate ships its generated code, so this binary\n\
                 is needed only when no shipped output matches the lexicons:\n\
                 a git checkout, or a lexicon changed since the last export.\n\
                 Run:\n\
                 \n\
                 \x20   cargo install proto-blue-codegen --version ~0.3.1\n\
                 \n\
                 then rebuild kryphocron-lexicons."
            ),
            BuildError::ShippedCodegenModified { expected, actual } => write!(
                f,
                "the shipped codegen output in `{SHIPPED_DIR}/` does not match its stamp.\n\
                 \n\
                 expected sha256 {expected}\n\
                 actual   sha256 {actual}\n\
                 \n\
                 The generated code was edited after export. Never edit it by\n\
                 hand; re-export with `{EXPORT_ENV}=1 cargo build`."
            ),
            BuildError::ShippedCodegenUnusable { stale } => write!(
                f,
                "{REQUIRE_SHIPPED_ENV} is set, but `{SHIPPED_DIR}/` {}.\n\
                 \n\
                 Re-export with `{EXPORT_ENV}=1 cargo build`.",
                if *stale {
                    "was generated from different lexicons"
                } else {
                    "is missing"
                }
            ),
            BuildError::CodegenSpawn(d) => write!(f, "could not spawn proto-blue-codegen: {d}"),
            BuildError::CodegenFailed(code) => {
                write!(f, "proto-blue-codegen exited with status {code}")
            }
            BuildError::ManifestParse(d) => {
                write!(f, "kryphocron-manifest.json parse error: {d}")
            }
            BuildError::ManifestSchemaVersion(v) => write!(
                f,
                "manifest_version `{v}` is not recognized.\n\
                 v0.1 supports manifest_version = \"1.0.0\" only;\n\
                 unrecognized schemas are rejected explicitly."
            ),
            BuildError::LockfileParse(d) => {
                write!(f, ".kryphocron-manifest.lock parse error: {d}")
            }
            BuildError::LockfileSchemaVersion(v) => {
                write!(f, "lock_version `{v}` is not recognized (v0.1 supports 1.0.0)")
            }
            BuildError::VersionParse(d) => write!(f, "version.json parse error: {d}"),
            BuildError::LexiconParse { path, detail } => {
                write!(f, "lexicon parse error at {path}: {detail}")
            }
            BuildError::DuplicateLexicon(nsid) => {
                write!(f, "duplicate lexicon NSID `{nsid}` in lexicons directory")
            }
            BuildError::NsidSetMismatch {
                lexicon_minus_manifest,
                manifest_minus_lexicon,
                lexicon_minus_codegen,
                codegen_minus_lexicon,
            } => {
                writeln!(f, "NSID set mismatch (three-way consistency)\n")?;
                if !lexicon_minus_manifest.is_empty() {
                    writeln!(f, "Lexicons present but missing from manifest:")?;
                    for n in lexicon_minus_manifest {
                        writeln!(f, "  {n}")?;
                    }
                    writeln!(f)?;
                }
                if !manifest_minus_lexicon.is_empty() {
                    writeln!(f, "Manifest entries with no corresponding lexicon:")?;
                    for n in manifest_minus_lexicon {
                        writeln!(f, "  {n}")?;
                    }
                    writeln!(f)?;
                }
                if !lexicon_minus_codegen.is_empty() {
                    writeln!(f, "Lexicons present but missing from codegen output:")?;
                    for n in lexicon_minus_codegen {
                        writeln!(f, "  {n}")?;
                    }
                    writeln!(f)?;
                }
                if !codegen_minus_lexicon.is_empty() {
                    writeln!(f, "Codegen output with no corresponding lexicon:")?;
                    for n in codegen_minus_lexicon {
                        writeln!(f, "  {n}")?;
                    }
                    writeln!(f)?;
                }
                write!(
                    f,
                    "Resolution: update kryphocron-manifest.json to match the\n\
                     lexicons/ directory, then regenerate."
                )
            }
            BuildError::TierImmutableViolated { nsid, locked, current } => write!(
                f,
                "lexicon `{nsid}` attempted tier change from `{locked}` to `{current}`. \
                 Tier is immutable; this is forbidden. To change semantics, introduce \
                 a new NSID as a successor lexicon (deprecate-and-replace)."
            ),
            BuildError::DeprecationMonotonicityViolated { nsid, locked, current } => write!(
                f,
                "lexicon `{nsid}` attempted deprecation reversal (locked={locked:?}, current={current:?}). \
                 deprecated_in is monotonic; once set, it cannot be removed or reversed."
            ),
            BuildError::SuccessorMonotonicityViolated { nsid, locked, current } => write!(
                f,
                "lexicon `{nsid}` attempted successor change (locked={locked:?}, current={current:?}). \
                 Once set, successor is immutable."
            ),
            BuildError::StaleLockfile { staging, committed } => write!(
                f,
                "lockfile is stale; regenerate and commit.\n\
                 \n\
                 The build script regenerated the lockfile based on the current\n\
                 manifest. The regenerated file does not match the committed one.\n\
                 \n\
                 To fix: copy the regenerated file over the committed one:\n\
                 \n\
                 \x20   cp {staging} {committed}\n\
                 \n\
                 and commit the change alongside the manifest update."
            ),
            BuildError::PrivateLexiconMissingAudienceRef { nsid, expected_ref } => write!(
                f,
                "private-tier lexicon `{nsid}` does not declare an audience-list reference field \
                 (`audienceList: string<format:at-uri>` referencing a `{expected_ref}` record).\n\
                 \n\
                 Private-tier lexicons must declare audience gating as an AT-URI \
                 reference to a `{expected_ref}` record, to be structurally consistent with \
                 their tier classification. Lexicons that are operator-internal infrastructure \
                 may set `audience_exempt: true` in their manifest entry with an \
                 `exemption_reason` documenting the substrate-class capability or oracle that \
                 gates access."
            ),
            BuildError::MissingExemptionReason(nsid) => write!(
                f,
                "lexicon `{nsid}` is marked `audience_exempt: true` but does not document an \
                 `exemption_reason`. Every exempt entry must identify the \
                 substrate-class capability or oracle that gates access."
            ),
            BuildError::AudienceMechanismMustBeExempt { nsid } => write!(
                f,
                "lexicon `{nsid}` is the audience mechanism itself; the manifest entry must \
                 set `audience_exempt: true` with an `exemption_reason`."
            ),
            BuildError::UnknownTier(t) => {
                write!(f, "unrecognized tier value `{t}` (expected `public` or `private`)")
            }
            BuildError::KindMismatch { nsid, kind, main_type } => write!(
                f,
                "manifest entry `{nsid}` has kind `{kind}` but its lexicon's `main` def is \
                 `{main_type}`. Set `kind` to match the lexicon (`record` is the default; \
                 procedures need `\"kind\": \"procedure\"`)."
            ),
            BuildError::RecordMissingTier(nsid) => write!(
                f,
                "record lexicon `{nsid}` has no `tier` in its manifest entry. Every record \
                 must be classified `public` or `private`."
            ),
            BuildError::ProcedureCarriesTierFields(nsid) => write!(
                f,
                "procedure lexicon `{nsid}` carries `tier`, `audience_exempt` or \
                 `exemption_reason` in its manifest entry. Tiers classify records; \
                 remove these fields from the procedure entry."
            ),
        }
    }
}

// Suppress dead-code on `Read` import in some build paths.
#[allow(dead_code)]
fn _suppress_read_unused() {
    let _: Option<&dyn Read> = None;
}

// Suppress dead-code on `Write` import for future use.
#[allow(dead_code)]
fn _suppress_write_unused() {
    let _: Option<&dyn Write> = None;
}
